//! The plugin's window: the front panel (the native window's and the page's drawing code) with the
//! machine's screen and LEDs, played with the mouse as on the page (keys and buttons held while
//! pressed, a drag across the keys a glissando, knobs dragged up / down or scrolled, MASTER a pot
//! that is the host's "Master" parameter), and a bar to load a firmware package.

use crate::engine::Cmd;
use crate::{map, panel, panel_smk, Clock, Fm1Params, Lead, Link};
use fm1_map::{KeysMode, Profile, Target};
use fm1_soc::Board;
use nih_plug::prelude::*;
use nih_plug_egui::{create_egui_editor, egui, resizable_window::ResizableWindow, widgets};
use std::sync::Arc;

/// A pointer's grab: what it hit (fm1-web's panel_hit codes), where it was, what it holds.
struct Grab {
    ctl: i32,
    last_y: f32,
    acc: f32,
    held: i32,
}

struct Ui {
    board: Board,
    base: Vec<u32>,
    buf: Vec<u32>,
    rgba: Vec<u8>,
    tex: Option<egui::TextureHandle>,
    /// what `tex` shows
    drawn: panel::Drawn,
    down: [bool; 64],
    enc_clicks: [i32; 8],
    turning: [u32; 9],
    /// SMK-37: its analog inputs as set (fm1_soc::smk's ANALOG_* indices)
    analog: [u16; 23],
    grab: Option<Grab>,
    wheel_acc: f32,
    /// `Fm1Params::flash_changes` as last passed on to the host
    flash_seen: u32,
    msg: String,
    msg_until: Option<std::time::Instant>,
    /// the file dialog's answer, while it is open
    picking: Option<(FileAction, Answer)>,
    job: Option<Job>,
    /// the controller profiles to choose from (built-ins and the user's)
    profiles: Vec<Profile>,
    /// a click on the panel learns that control instead of pressing it
    learn_mode: bool,
    labels: bool,
    /// the profile as the machine's thread last published it, and its revision
    map_rev: u64,
    map_profile: Option<Profile>,
    map_labels: u32,
}

impl Default for Ui {
    fn default() -> Self {
        let mut analog = [0; 23];
        analog[fm1_soc::smk::ANALOG_PITCH as usize] = fm1_soc::smk::PITCH_REST;
        analog[fm1_soc::smk::ANALOG_MOD as usize] = fm1_soc::smk::MOD_REST;
        Ui {
            board: Board::Fm1,
            base: Vec::new(),
            buf: Vec::new(),
            rgba: Vec::new(),
            tex: None,
            drawn: panel::Drawn::default(),
            down: [false; 64],
            enc_clicks: [0; 8],
            turning: [0; 9],
            analog,
            grab: None,
            wheel_acc: 0.0,
            flash_seen: 0,
            msg: String::new(),
            msg_until: None,
            picking: None,
            job: None,
            profiles: Vec::new(),
            learn_mode: false,
            labels: false,
            map_rev: 0,
            map_profile: None,
            map_labels: 0,
        }
    }
}

const NKEY: i32 = 37;

/// `flash_rev`'s next value: one more than the project holds now, wrapping at 256, so it always
/// differs from the value a host restored (the counter that drives it starts at 0 in a new
/// instance, while the parameter comes back from the project).
fn next_flash_rev(current: i32) -> i32 {
    (current + 1) % 256
}

pub fn create(params: Arc<Fm1Params>, link: Arc<Link>) -> Option<Box<dyn Editor>> {
    // (the state outlives a window: one opened again has a new egui context, so the panel's
    // texture, which belongs to the old one, is made again)
    let params_build = params.clone();
    let build = move |_: &egui::Context, ui: &mut Ui| {
        ui.tex = None;
        ui.drawn = panel::Drawn::default();
        ui.grab = None;
        ui.flash_seen = params_build.flash_changes.load(std::sync::atomic::Ordering::Relaxed);
    };
    create_egui_editor(params.editor_state.clone(), Ui::default(), build, move |ctx, setter, ui| {
        // The firmware wrote its flash: the host is told a parameter moved, the only way it learns
        // the state it would save is another now (see `Fm1Params::flash_rev`).
        let changes = params.flash_changes.load(std::sync::atomic::Ordering::Relaxed);
        if changes != ui.flash_seen {
            ui.flash_seen = changes;
            setter.begin_set_parameter(&params.flash_rev);
            setter.set_parameter(&params.flash_rev, next_flash_rev(params.flash_rev.value()));
            setter.end_set_parameter(&params.flash_rev);
        }
        let (lcd, leds, pads, board, booted, halted, speed, late) = {
            let v = link.shared.view.lock().unwrap();
            (v.lcd.clone(), v.leds, v.pads, v.board, v.booted, v.halted, v.speed, v.late)
        };
        if board != ui.board || ui.base.is_empty() {
            ui.board = board;
            ui.base = if board == Board::Smk37 { panel_smk::base() } else { panel::base(panel::Theme::by_name("default")) };
            ui.buf = vec![0; ui.base.len()];
            ui.drawn = panel::Drawn::default();
        }
        let smk = board == Board::Smk37;
        let (w, h) = if smk { (panel_smk::W, panel_smk::H) } else { (panel::W, panel::H) };

        // (all of it inside the window with a corner to drag, so that its size is the whole window's)
        ResizableWindow::new("window").min_size([600.0, 440.0]).show(ctx, &params.editor_state, |root| {
        egui::TopBottomPanel::top("bar").show_inside(root, |bar| {
            bar.horizontal_wrapped(|bar| {
                if ui.msg_until.is_some_and(|until| std::time::Instant::now() >= until) {
                    ui.msg.clear(); ui.msg_until = None;
                }
                if let Some(result) = ui.job.as_ref().and_then(|job| job.lock().unwrap().take()) {
                    ui.job = None;
                    ui.msg_until = result.as_ref().ok().map(|_| std::time::Instant::now() + std::time::Duration::from_secs(3));
                    ui.msg = match result { Ok(message) => message, Err(error) => error };
                }
                let name = params.firmware.lock().unwrap().name.clone();
                let idle = ui.picking.is_none() && ui.job.is_none();
                if bar.add_enabled(idle, egui::Button::new("Load firmware / save…"))
                    .on_hover_text("Open a .fwsc firmware package or a shared .fm1save setup").clicked() {
                    ui.picking = Some((FileAction::Load, pick(FileAction::Load, &name)));
                }
                let has_firmware = !params.firmware.lock().unwrap().pkg.is_empty();
                if bar.add_enabled(idle && has_firmware, egui::Button::new("Export save…"))
                    .on_hover_text("Share the running firmware, patches and settings as a .fm1save file").clicked() {
                    ui.picking = Some((FileAction::Export, pick(FileAction::Export, &name)));
                }
                let chosen = ui.picking.as_ref().and_then(|(action, answer)|
                    answer.lock().unwrap().take().map(|path| (*action, path)));
                if let Some((action, path)) = chosen {
                    ui.picking = None;
                    if let Some(path) = path {
                        ui.msg_until = None;
                        ui.msg = if matches!(action, FileAction::Load) { "Loading save…" } else { "Exporting live flash…" }.into();
                        ui.job = Some(file_job(action, path, params.clone(), link.clone()));
                    }
                }
                bar.label(egui::RichText::new(if name.is_empty() { "no firmware".into() } else { name }).strong());
                bar.separator();
                bar.label("MIDI channel");
                bar.add(widgets::ParamSlider::for_param(&params.channel, setter).with_width(90.0));
                bar.label("CPU clock").on_hover_text("The emulated FM-1's clock, 240 MHz as on the chip. Lower it if this computer can't keep up with a heavy firmware (\"frames late\"); raise it if a firmware runs out of time. Changing it restarts the firmware");
                // a menu in the clocks' order (the parameter's own order keeps v0.2.0's projects)
                enum_menu(bar, setter, "clock", &params.clock, &Clock::ALL, 90.0, Clock::name);
                bar.label("Lead").on_hover_text("How far ahead of the host the firmware runs, beyond one host block: a note you play waits this long, plus the host's own buffers, before it sounds. 23 ms is room for any firmware; try less, and go back up if \"frames late\" appear in the status bar. An AU host learns the new latency when the plugin is loaded again");
                enum_menu(bar, setter, "lead", &params.lead, &Lead::ALL, 70.0, Lead::name);
                let mut sync = params.host_sync.value();
                if bar.checkbox(&mut sync, "Host sync").on_hover_text("Send the host's tempo to the firmware as MIDI clock, with start and stop when the host starts and stops").changed() {
                    setter.begin_set_parameter(&params.host_sync);
                    setter.set_parameter(&params.host_sync, sync);
                    setter.end_set_parameter(&params.host_sync);
                }
                bar.separator();
                // the recorder: a WAV of the output, as the machine's thread reports it
                let (file, said) = {
                    let mut r = params.rec.lock().unwrap();
                    (r.file.clone(), r.msg.take())
                };
                if let Some(said) = said {
                    ui.msg = said;
                    ui.msg_until = Some(std::time::Instant::now() + std::time::Duration::from_secs(4));
                }
                let rec_label = match &file {
                    Some((_, frames)) => format!("■ Stop  {}:{:02}", frames / 44_100 / 60, frames / 44_100 % 60),
                    None => "● Record".into(),
                };
                if bar.add_enabled(booted, egui::Button::new(rec_label))
                    .on_hover_text("Write the FM-1's output to a WAV (44.1 kHz, 16-bit) in your Music folder's fm1-emu").clicked() {
                    let _ = link.cmds.send(Cmd::Record);
                }
                bar.separator();
                let stopped = params.halt.lock().unwrap().clone();
                let status = if !ui.msg.is_empty() {
                    ui.msg.clone()
                } else if let Some(why) = stopped.filter(|_| !booted || halted) {
                    why
                } else if !booted {
                    "Open a .fwsc firmware or shared .fm1save to start".into()
                } else if halted {
                    "The firmware stopped: an instruction the emulator does not know".into()
                } else {
                    let late = if late > 0 { format!(", {late} frames late in the last second") } else { String::new() };
                    if speed > 0.0 { format!("could run {speed:.1}x real time{late}") } else { format!("starting{late}") }
                };
                bar.label(status);
            });
        });

        // the MIDI controller: its profile, learning, labels, the keys' mode
        let (keys_mode, learning, map_down, map_enc, map_save, map_labels, map_msg) = {
            let mut v = params.map.lock().unwrap();
            if v.rev != ui.map_rev {
                ui.map_rev = v.rev;
                // (MASTER is the host's parameter here: the labels leave its bindings out)
                ui.map_profile = v.profile.clone().map(|mut p| {
                    p.bindings.retain(|b| b.to != Target::Master);
                    p
                });
            }
            (v.keys_mode, v.learning, v.down, v.enc, v.save.take(), v.labels, v.msg.take())
        };
        if map_labels != ui.map_labels {
            ui.map_labels = map_labels;
            ui.labels = !ui.labels;
        }
        if let Some(msg) = map_msg {
            ui.msg = msg;
            ui.msg_until = Some(std::time::Instant::now() + std::time::Duration::from_secs(4));
        }
        if let Some(p) = map_save {
            // a learned profile, to the user's profiles (here, not on the machine's thread)
            match fm1_map::save_user(&p) {
                Ok(_) => ui.msg = format!("Learned: saved as {}", p.name),
                Err(e) => ui.msg = format!("Learned, not saved: {e}"),
            }
            ui.msg_until = Some(std::time::Instant::now() + std::time::Duration::from_secs(4));
        }
        if ui.profiles.is_empty() {
            ui.profiles = fm1_map::all_profiles().0;
        }
        egui::TopBottomPanel::top("controller").show_inside(root, |bar| {
            bar.horizontal_wrapped(|bar| {
                bar.label("Controller").on_hover_text("A MIDI controller as the FM-1's panel: its pads hold the buttons, its knobs turn the encoders, its keys press the panel's keys (or go to the firmware's MIDI IN). Profiles are JSON; yours are saved in your settings folder's fm1-emu\\controllers");
                let now = ui.map_profile.as_ref().map(|p| p.name.clone());
                let mut pick: Option<Option<Profile>> = None;
                egui::ComboBox::from_id_salt("profile").width(170.0)
                    .selected_text(now.clone().unwrap_or_else(|| "Off (MIDI IN only)".into()))
                    .show_ui(bar, |menu| {
                        if menu.selectable_label(now.is_none(), "Off (MIDI IN only)").clicked() {
                            pick = Some(None);
                        }
                        for p in &ui.profiles {
                            if menu.selectable_label(now.as_deref() == Some(p.name.as_str()), p.name.as_str()).on_hover_text(p.notes.as_str()).clicked() {
                                pick = Some(Some(p.clone()));
                            }
                        }
                    });
                if let Some(p) = pick {
                    {
                        let mut c = params.controller.lock().unwrap();
                        c.chosen = true;
                        c.profile = p.clone();
                    }
                    map::remember(p.as_ref());
                    let _ = link.cmds.send(Cmd::Map(p));
                }
                if bar.small_button("⟳").on_hover_text("Read the profiles again (after editing a file)").clicked() {
                    ui.profiles = fm1_map::all_profiles().0;
                }
                let on = ui.map_profile.is_some();
                if on {
                    bar.label("Keys");
                    egui::ComboBox::from_id_salt("keys-mode").width(100.0).selected_text(keys_mode.name()).show_ui(bar, |menu| {
                        for k in [KeysMode::Panel, KeysMode::Midi, KeysMode::Auto] {
                            if menu.selectable_label(k == keys_mode, k.name()).clicked() && k != keys_mode {
                                let _ = link.cmds.send(Cmd::KeysMode(k));
                            }
                        }
                    }).response.on_hover_text("Panel keys: your keys press the FM-1's keys (every firmware, every layer). MIDI IN: they play the firmware over MIDI, with your keyboard's range. Auto: MIDI IN, but the panel's keys while a function button (FX..SEQ) is held");
                    let learn = bar.toggle_value(&mut ui.learn_mode, if learning.is_some() { "Learning…" } else { "Learn" })
                        .on_hover_text("Click a knob, button or key on the panel, then move or press a control of your controller. A key: press the note that should play it");
                    if learn.changed() {
                        ui.labels |= ui.learn_mode;
                        if !ui.learn_mode {
                            let _ = link.cmds.send(Cmd::Learn(None));
                        }
                    }
                    if let Some(t) = learning {
                        bar.label(format!("{t}: move a control"));
                        if bar.small_button("Unbind").clicked() {
                            let t = if matches!(t, fm1_map::Target::Key(_)) { fm1_map::Target::Keys } else { t };
                            let _ = link.cmds.send(Cmd::Unbind(t));
                        }
                    }
                    bar.checkbox(&mut ui.labels, "Labels").on_hover_text("Show what each panel control is bound to");
                }
            });
        });


        egui::CentralPanel::default().frame(egui::Frame::NONE.fill(egui::Color32::from_rgb(0x18, 0x19, 0x1b))).show_inside(root, |c| {
            let avail = c.available_rect_before_wrap();
            let k = (avail.width() / w as f32).min(avail.height() / h as f32);
            let rect = egui::Rect::from_center_size(avail.center(), egui::vec2(w as f32 * k, h as f32 * k));
            let resp = c.allocate_rect(rect, egui::Sense::click_and_drag());
            let at = |p: egui::Pos2| ((p.x - rect.min.x) / k, (p.y - rect.min.y) / k);

            // the pointer
            let (pressed, released, pos, scroll) =
                ctx.input(|i| (i.pointer.primary_pressed(), i.pointer.primary_released(), i.pointer.interact_pos(), i.raw_scroll_delta.y));
            if pressed && resp.hovered() {
                if let Some(p) = pos {
                    let (x, y) = at(p);
                    let ctl = hit(smk, x, y);
                    let mut g = Grab { ctl, last_y: y, acc: 0.0, held: -1 };
                    let learn_target = if ui.learn_mode && !smk { map::target_of_hit(ctl) } else { None };
                    if let Some(t) = learn_target {
                        let _ = link.cmds.send(Cmd::Learn(Some(t)));
                        g.ctl = -1; // (learning, not pressing)
                    } else if (100..200).contains(&ctl) {
                        g.held = ctl - 100;
                        if smk && g.held < NKEY {
                            velocity(&link, panel_smk_hit_y(x, y));
                        }
                        key(ui, &link, g.held, true);
                    } else if smk && ctl >= 200 {
                        slide(ui, &link, ctl, y);
                    } else if !smk && ctl == 7 {
                        setter.begin_set_parameter(&params.master);
                    }
                    ui.grab = Some(g);
                }
            }
            if let (Some(g), Some(p)) = (ui.grab.as_mut(), pos) {
                let (x, y) = at(p);
                let keys = if smk { 0..NKEY } else { 14..41 };
                if (100..200).contains(&g.ctl) && keys.contains(&g.held) {
                    let h = hit(smk, x, y);
                    if keys.contains(&(h - 100)) && h - 100 != g.held {
                        let old = g.held;
                        g.held = h - 100;
                        let new = g.held;
                        key(ui, &link, old, false);
                        if smk {
                            velocity(&link, panel_smk_hit_y(x, y));
                        }
                        key(ui, &link, new, true);
                    }
                } else if smk && g.ctl >= 300 {
                    let ctl = g.ctl;
                    slide(ui, &link, ctl, y);
                } else if g.ctl >= 0 && g.ctl < if smk { 8 } else { 7 } {
                    // 12 px of drag a click
                    g.acc += g.last_y - y;
                    let clicks = (g.acc / 12.0).trunc();
                    g.acc -= clicks * 12.0;
                    let ctl = g.ctl;
                    if clicks != 0.0 {
                        turn(ui, &link, smk, ctl, clicks as i32);
                    }
                } else if !smk && g.ctl == 7 {
                    let v = (params.master.value() + (g.last_y - y) * 4.0 / 1023.0).clamp(0.0, 1.0);
                    setter.set_parameter(&params.master, v);
                    ui.turning[7] = 10;
                }
                if let Some(g) = ui.grab.as_mut() {
                    g.last_y = y;
                }
            }
            if released {
                if let Some(g) = ui.grab.take() {
                    if g.held >= 0 {
                        key(ui, &link, g.held, false);
                    }
                    if smk && (200..216).contains(&g.ctl) {
                        analog(ui, &link, (g.ctl - 200) as usize, 0); // a pad let go
                    }
                    if smk && g.ctl == 400 {
                        analog(ui, &link, fm1_soc::smk::ANALOG_PITCH as usize, fm1_soc::smk::PITCH_REST); // springs back
                    }
                    if !smk && g.ctl == 7 {
                        setter.end_set_parameter(&params.master);
                    }
                }
            }
            if scroll != 0.0 && resp.hovered() {
                if let Some(p) = pos {
                    let (x, y) = at(p);
                    let h = hit(smk, x, y);
                    if smk && (300..304).contains(&h) {
                        let i = 16 + (h - 300) as usize;
                        analog(ui, &link, i, (ui.analog[i] as f32 + scroll * 2.0).clamp(0.0, 1023.0) as u16);
                    } else if !smk && h == 7 {
                        let v = (params.master.value() + scroll * 0.5 / 1023.0).clamp(0.0, 1.0);
                        setter.begin_set_parameter(&params.master);
                        setter.set_parameter(&params.master, v);
                        setter.end_set_parameter(&params.master);
                    } else if (0..if smk { 8 } else { 7 }).contains(&h) {
                        ui.wheel_acc += scroll;
                        while ui.wheel_acc >= 40.0 {
                            ui.wheel_acc -= 40.0;
                            turn(ui, &link, smk, h, 1);
                        }
                        while ui.wheel_acc <= -40.0 {
                            ui.wheel_acc += 40.0;
                            turn(ui, &link, smk, h, -1);
                        }
                    }
                }
            }

            // the panel, when it shows something else than the texture does
            let changed = if smk {
                let a = &ui.analog;
                let st = panel_smk::State {
                    lcd: &lcd,
                    enc_clicks: &ui.enc_clicks,
                    turning: &std::array::from_fn(|i| ui.turning[i]),
                    down: &ui.down,
                    leds: &std::array::from_fn(|i| leds[i]),
                    pads: &pads,
                    pad_force: &std::array::from_fn(|p| a[p]),
                    faders: &std::array::from_fn(|f| a[16 + f]),
                    pitch: a[fm1_soc::smk::ANALOG_PITCH as usize],
                    modw: a[fm1_soc::smk::ANALOG_MOD as usize],
                };
                let changed = st.changed(&mut ui.drawn, ());
                if changed {
                    panel_smk::draw(&mut ui.buf, &ui.base, &st);
                }
                changed
            } else {
                let st = panel::State {
                    lcd: &lcd,
                    enc_clicks: &std::array::from_fn(|i| ui.enc_clicks[i] + map_enc[i]),
                    pot: (params.master.value() * 1023.0).round() as u16,
                    down: &std::array::from_fn(|i| ui.down[i] || map_down[i]),
                    leds: &leds,
                    turning: &std::array::from_fn(|i| ui.turning[i]),
                };
                let changed = st.changed(&mut ui.drawn, ui.labels.then_some((ui.map_rev, learning)));
                if changed {
                    panel::draw(&mut ui.buf, &ui.base, &st, panel::Theme::by_name("default"));
                    if ui.labels {
                        if let Some(p) = &ui.map_profile {
                            crate::labels::draw(&mut ui.buf, p, learning);
                        }
                    }
                }
                changed
            };
            for t in ui.turning.iter_mut() {
                *t = t.saturating_sub(1);
            }
            if changed {
                ui.rgba.clear();
                ui.rgba.extend(ui.buf.iter().flat_map(|p| [(p >> 16) as u8, (p >> 8) as u8, *p as u8, 255]));
                let img = egui::ColorImage::from_rgba_unmultiplied([w, h], &ui.rgba);
                match ui.tex.as_mut() {
                    Some(t) if t.size() == [w, h] => t.set(img, egui::TextureOptions::LINEAR),
                    _ => ui.tex = Some(ctx.load_texture("panel", img, egui::TextureOptions::LINEAR)),
                }
            }
            if let Some(t) = &ui.tex {
                c.painter().image(t.id(), rect, egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)), egui::Color32::WHITE);
            }
        });
        });
        ctx.request_repaint_after(std::time::Duration::from_millis(33));
    })
}

/// Ask for a package. The dialog runs modally, so not from inside the window's frame: macOS
/// sends the window events while it is open (a mouse leaving it), and the window's code is still
/// in the frame then (in GarageBand's AU host that aborts). On macOS it opens from the main queue
/// once the frame is done; elsewhere on a thread of its own. On Windows it gets the window the
/// click came from (the host's window around the plugin) as its owner, so it opens on top of it
/// and that window takes no clicks until it closes; without one it opened behind the host. The
/// answer lands in the returned slot (a path, or None if cancelled).
type Answer = Arc<std::sync::Mutex<Option<Option<std::path::PathBuf>>>>;
/// A menu for an enum parameter, in the order given (not the enum's own, which the saved index
/// keeps), setting it through the host.
fn enum_menu<T: Enum + PartialEq + Copy + 'static>(
    bar: &mut egui::Ui, setter: &ParamSetter, salt: &str, param: &EnumParam<T>, order: &[T], width: f32, name: fn(T) -> String,
) {
    let now = param.value();
    egui::ComboBox::from_id_salt(salt).width(width).selected_text(name(now)).show_ui(bar, |menu| {
        for &v in order {
            if menu.selectable_label(v == now, name(v)).clicked() && v != now {
                setter.begin_set_parameter(param);
                setter.set_parameter(param, v);
                setter.end_set_parameter(param);
            }
        }
    });
}

type Job = Arc<std::sync::Mutex<Option<Result<String, String>>>>;
#[derive(Clone, Copy)]
enum FileAction { Load, Export }

fn pick(action: FileAction, name: &str) -> Answer {
    let answer: Answer = Default::default();
    let slot = answer.clone();
    let name: String = name.chars().take(100).map(|c|
        if c.is_alphanumeric() || " _-".contains(c) { c } else { '_' }).collect();
    #[cfg(target_os = "windows")]
    let owner = win_owner::foreground();
    let ask = move || {
        let dialog = rfd::FileDialog::new();
        #[cfg(target_os = "windows")]
        let dialog = match &owner { Some(o) => dialog.set_parent(o), None => dialog };
        let path = match action {
            FileAction::Load => dialog
                .add_filter("FM-1 firmware or shared save", &["fwsc", "fm1save", "json"]).pick_file(),
            FileAction::Export => dialog.add_filter("FM-1 shared save", &["fm1save"])
                .set_file_name(format!("{}.fm1save", if name.is_empty() { "FM-1" } else { &name })).save_file(),
        };
        *slot.lock().unwrap() = Some(path);
    };
    #[cfg(target_os = "macos")]
    dispatch2::DispatchQueue::main().exec_async(ask);
    #[cfg(not(target_os = "macos"))]
    std::thread::spawn(ask);
    answer
}

/// The window a Windows file dialog belongs to: the foreground window when the button was
/// clicked, as a raw-window-handle for rfd.
#[cfg(target_os = "windows")]
mod win_owner {
    use raw_window_handle::{DisplayHandle, HandleError, HasDisplayHandle, HasWindowHandle,
                            RawWindowHandle, Win32WindowHandle, WindowHandle};
    use std::num::NonZeroIsize;

    #[link(name = "user32")]
    extern "system" { fn GetForegroundWindow() -> isize; }

    pub struct Owner(NonZeroIsize);

    pub fn foreground() -> Option<Owner> {
        NonZeroIsize::new(unsafe { GetForegroundWindow() }).map(Owner)
    }

    impl HasWindowHandle for Owner {
        fn window_handle(&self) -> Result<WindowHandle<'_>, HandleError> {
            let raw = RawWindowHandle::Win32(Win32WindowHandle::new(self.0));
            // the handle came from the OS and is only used while the dialog is up
            Ok(unsafe { WindowHandle::borrow_raw(raw) })
        }
    }

    impl HasDisplayHandle for Owner {
        fn display_handle(&self) -> Result<DisplayHandle<'_>, HandleError> {
            Ok(DisplayHandle::windows())
        }
    }
}

// File I/O, hashing and serialization never run in the audio callback or window frame.
// The machine acknowledges imports only after a validated boot has replaced the old setup.
fn file_job(action: FileAction, mut path: std::path::PathBuf, params: Arc<Fm1Params>, link: Arc<Link>) -> Job {
    let job: Job = Default::default();
    let result = job.clone();
    std::thread::spawn(move || {
        if matches!(action, FileAction::Export) && path.extension().is_none() { path.set_extension("fm1save"); }
        let run = || -> Result<String, String> {
            match action {
                FileAction::Load => {
                    let current = params.firmware.lock().unwrap().clone();
                    let data = crate::savefile::read_with_firmware(&path, Some(&current))?;
                    let firmware = data.firmware.clone();
                    let (tx, rx) = std::sync::mpsc::channel();
                    link.cmds.send(Cmd::Load { firmware: data.firmware, sectors: data.sectors, reply: tx })
                        .map_err(|_| "the machine stopped".to_owned())?;
                    rx.recv().map_err(|_| "the machine stopped while loading".to_owned())??;
                    Ok(format!("Loaded {}", firmware.name))
                }
                FileAction::Export => {
                    let firmware = params.firmware.lock().unwrap().clone();
                    if firmware.pkg.is_empty() { return Err("load a firmware first".into()); }
                    let (tx, rx) = std::sync::mpsc::channel();
                    link.cmds.send(Cmd::Snapshot { pkg: firmware.pkg.clone(), reply: tx })
                        .map_err(|_| "the machine stopped".to_owned())?;
                    let sectors = rx.recv().map_err(|_| "the machine stopped while exporting".to_owned())??;
                    crate::savefile::write(&path, &crate::savefile::SaveData { firmware, sectors })?;
                    Ok(format!("Exported {}", path.file_name().unwrap_or_default().to_string_lossy()))
                }
            }
        };
        // (the error says which of the two it was: a refused load once read "Save file: …", #56)
        let what = match action { FileAction::Load => "Load", FileAction::Export => "Export" };
        *result.lock().unwrap() = Some(run().map_err(|e| format!("{what}: {e}")));
    });
    job
}

/// fm1-web's `panel_hit` codes: -1 nothing, 0..6 an encoder (FM-1; SMK-37 0..7 K1..K8), 7 the
/// FM-1's pot, 100 + id a button or key, SMK-37: 200 + p a pad, 300 + f a fader, 400 / 401 the
/// pitch / mod wheel.
fn hit(smk: bool, x: f32, y: f32) -> i32 {
    if smk {
        return match panel_smk::hit(x, y) {
            Some(panel_smk::Ctl::Enc(i)) => i as i32,
            Some(panel_smk::Ctl::Btn(id)) | Some(panel_smk::Ctl::Key(id, _)) => 100 + id as i32,
            Some(panel_smk::Ctl::Pad(p)) => 200 + p as i32,
            Some(panel_smk::Ctl::Fader(f)) => 300 + f as i32,
            Some(panel_smk::Ctl::Pitch) => 400,
            Some(panel_smk::Ctl::Mod) => 401,
            None => -1,
        };
    }
    match panel::hit(x, y) {
        Some(panel::Ctl::Enc(i)) => i as i32,
        Some(panel::Ctl::Pot) => 7,
        Some(panel::Ctl::Btn(id)) | Some(panel::Ctl::Key(id)) => 100 + id as i32,
        None => -1,
    }
}

/// How far down a key the SMK-37's panel was hit (0 top .. 1 bottom).
fn panel_smk_hit_y(x: f32, y: f32) -> f32 {
    match panel_smk::hit(x, y) {
        Some(panel_smk::Ctl::Key(_, f)) => f,
        _ => 0.5,
    }
}

fn key(ui: &mut Ui, link: &Link, id: i32, down: bool) {
    if !(0..64).contains(&id) || ui.down[id as usize] == down {
        return;
    }
    ui.down[id as usize] = down;
    let _ = link.cmds.send(Cmd::Key { id: id as u8, down });
}

fn turn(ui: &mut Ui, link: &Link, smk: bool, i: i32, clicks: i32) {
    ui.enc_clicks[i as usize] += clicks;
    ui.turning[i as usize] = 10;
    let enc = if smk { i as u8 } else { panel::ENCS[i as usize].1 };
    let _ = link.cmds.send(Cmd::Enc { enc, clicks });
}

fn analog(ui: &mut Ui, link: &Link, i: usize, v: u16) {
    if ui.analog[i] != v {
        ui.analog[i] = v;
        let _ = link.cmds.send(Cmd::Analog { idx: i as u8, value: v });
    }
}

/// SMK-37: a pad pressed, a fader or a wheel dragged.
fn slide(ui: &mut Ui, link: &Link, ctl: i32, y: f32) {
    if ctl < 300 {
        analog(ui, link, (ctl - 200) as usize, 700);
    } else if ctl < 400 {
        let f = (ctl - 300) as usize;
        analog(ui, link, 16 + f, panel_smk::fader_value(f, y));
    } else {
        let pitch = ctl == 400;
        analog(ui, link, if pitch { 20 } else { 21 }, panel_smk::wheel_value(pitch, y));
    }
}

/// SMK-37: the next keys' velocity, from how far down the key was hit (fm1-web's curve).
fn velocity(link: &Link, f: f32) {
    let us = (80000f32.ln() + (2000f32.ln() - 80000f32.ln()) * f.clamp(0.0, 1.0)).exp();
    let _ = link.cmds.send(Cmd::Vel(us as u32));
}

#[cfg(test)]
mod tests {
    use super::next_flash_rev;

    /// A host restored the parameter at n and one flash write follows: the next value must differ
    /// from n, or a host that compares values sees no change and drops that edit. The counter that
    /// drives it restarts at 0 in a new instance, so n and the counter cannot be compared.
    #[test]
    fn one_flash_write_moves_off_what_a_host_restored() {
        assert_ne!(next_flash_rev(1), 1);
        assert_eq!(next_flash_rev(1), 2);
        assert_eq!(next_flash_rev(255), 0);
        assert_eq!(next_flash_rev(0), 1);
    }
}
