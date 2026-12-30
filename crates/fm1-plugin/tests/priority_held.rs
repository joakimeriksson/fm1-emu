//! A host whose process macOS holds below the priority (a background process, a CI runner): the
//! calls succeed but the thread stays where it was, and the status bar says so (its own process:
//! the hold is the whole process's).
#![cfg(target_os = "macos")]

use fm1_plugin::engine::{self, Shared, View};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

extern "C" {
    fn setpriority(which: i32, who: u32, prio: i32) -> i32;
}

const PRIO_DARWIN_PROCESS: i32 = 4;
const PRIO_DARWIN_BG: i32 = 0x1000;

#[test]
fn a_host_held_below_the_priority_is_said() {
    // SAFETY: a plain call on this process
    assert_eq!(unsafe { setpriority(PRIO_DARWIN_PROCESS, 0, PRIO_DARWIN_BG) }, 0, "setpriority");
    let shared = Arc::new(Shared {
        view: Mutex::new(View { lcd: vec![0; 240 * 240], leds: [0.0; 41], pads: [0; 16], board: fm1_soc::Board::Fm1, booted: false, halted: false, speed: 0.0, starved: 0, late: 0 }),
        quit: Default::default(),
    });
    let params = Arc::new(fm1_plugin::Fm1Params::default());
    let (_tx, rx) = mpsc::channel();
    let (_midi, midi_rx) = rtrb::RingBuffer::new(64);
    let (audio_tx, _audio) = rtrb::RingBuffer::new(16384);
    let (sh, p) = (shared.clone(), params.clone());
    let t = std::thread::spawn(move || engine::run(sh, p, rx, midi_rx, audio_tx));
    let started = Instant::now();
    let said = loop {
        if let Some(msg) = params.rec.lock().unwrap().msg.clone() {
            break msg;
        }
        assert!(started.elapsed() < Duration::from_secs(5), "nothing said about the priority");
        std::thread::sleep(Duration::from_millis(5));
    };
    assert!(said.contains("macOS holds this host"), "{said}");
    shared.quit.store(true, std::sync::atomic::Ordering::Relaxed);
    t.join().unwrap();
}
