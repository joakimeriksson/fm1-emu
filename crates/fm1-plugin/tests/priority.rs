//! The machine's thread on macOS: just above the host's window, and it stays there.
#![cfg(target_os = "macos")]

use fm1_plugin::engine::{self, Cmd, Shared, View};
use std::os::unix::thread::JoinHandleExt;
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

#[repr(C)]
struct ThreadExtendedInfo {
    user_time: u64,
    system_time: u64,
    cpu_usage: i32,
    policy: i32,
    run_state: i32,
    flags: i32,
    sleep_time: i32,
    curpri: i32,
    priority: i32,
    maxpriority: i32,
    name: [u8; 64],
}

extern "C" {
    fn getpriority(which: i32, who: u32) -> i32;
    fn pthread_mach_thread_np(thread: usize) -> u32;
    fn thread_info(thread: u32, flavor: u32, info: *mut ThreadExtendedInfo, count: *mut u32) -> i32;
}

/// One test at a time: on a CPU of few threads only one machine's thread is raised.
static ALONE: Mutex<()> = Mutex::new(());

const THREAD_EXTENDED_INFO: u32 = 5;
const POLICY_TIMESHARE: i32 = 1;

/// The thread's policy and its priority now.
fn sched(thread: usize) -> (i32, i32) {
    let info = info(thread);
    (info.policy, info.curpri)
}

/// 48 for a process at the usual nice 0: past a window's 46 and the front app's 47, below the 55
/// and up of real-time audio. (A nice process starts lower, and the machine's thread with it.)
fn raised() -> i32 {
    // SAFETY: a plain call; PRIO_PROCESS (0) of this process (0)
    31 - unsafe { getpriority(0, 0) } + 17
}

fn info(thread: usize) -> ThreadExtendedInfo {
    // SAFETY: zeroes are a valid ThreadExtendedInfo, whose 28 words the count says
    let mut info: ThreadExtendedInfo = unsafe { std::mem::zeroed() };
    let mut count = 28;
    // SAFETY: the thread is not joined yet
    let r = unsafe { thread_info(pthread_mach_thread_np(thread), THREAD_EXTENDED_INFO, &mut info, &mut count) };
    assert_eq!(r, 0, "thread_info");
    info
}

fn shared() -> Arc<Shared> {
    Arc::new(Shared {
        view: Mutex::new(View { lcd: vec![0; 240 * 240], leds: [0.0; 41], pads: [0; 16], board: fm1_soc::Board::Fm1, booted: false, halted: false, speed: 0.0, starved: 0, late: 0 }),
        quit: Default::default(),
    })
}

#[test]
fn the_machines_thread_runs_just_above_the_hosts_window() {
    let _alone = ALONE.lock().unwrap_or_else(|e| e.into_inner());
    let shared = shared();
    let (_tx, rx) = mpsc::channel();
    let (_midi, midi_rx) = rtrb::RingBuffer::new(64);
    let (audio_tx, _audio) = rtrb::RingBuffer::new(16384);
    let sh = shared.clone();
    let t = std::thread::spawn(move || engine::run(sh, Arc::new(fm1_plugin::Fm1Params::default()), rx, midi_rx, audio_tx));
    let thread = t.as_pthread_t() as usize;
    let started = Instant::now();
    while sched(thread).1 != raised() {
        assert!(started.elapsed() < Duration::from_secs(5), "the machine's thread at {}, not {}", sched(thread).1, raised());
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_ne!(sched(thread).0, POLICY_TIMESHARE, "a timeshare priority: macOS lowers it on a busy Mac");
    shared.quit.store(true, std::sync::atomic::Ordering::Relaxed);
    t.join().unwrap();
}

/// A host that takes every frame as soon as it is made: the machine never gets ahead, as with a
/// firmware slower than real time. Needs reference/firmwares/felucca.fwsc (tools/fetch_firmwares.mjs).
#[test]
fn the_machines_thread_keeps_its_priority_when_it_cannot_keep_up() {
    let _alone = ALONE.lock().unwrap_or_else(|e| e.into_inner());
    let pkg = match std::fs::read(concat!(env!("CARGO_MANIFEST_DIR"), "/../../reference/firmwares/felucca.fwsc")) {
        Ok(p) => p,
        Err(_) => return eprintln!("no reference/firmwares/felucca.fwsc: skipped"),
    };
    let shared = shared();
    let (tx, rx) = mpsc::channel();
    let (_midi, midi_rx) = rtrb::RingBuffer::new(64);
    let (audio_tx, mut audio) = rtrb::RingBuffer::new(16384);
    let sh = shared.clone();
    let t = std::thread::spawn(move || engine::run(sh, Arc::new(fm1_plugin::Fm1Params::default()), rx, midi_rx, audio_tx));
    let thread = t.as_pthread_t() as usize;
    tx.send(Cmd::Block(1024)).unwrap();
    tx.send(Cmd::Boot { pkg: Arc::new(pkg), sectors: Vec::new() }).unwrap();
    let started = Instant::now();
    while sched(thread).1 != raised() {
        assert!(started.elapsed() < Duration::from_secs(5), "the machine's thread at {}, not {}", sched(thread).1, raised());
        std::thread::sleep(Duration::from_millis(1));
    }
    // macOS demotes a fixed priority after about a second without blocking
    let (started, mut readings, mut lower) = (Instant::now(), 0, Vec::new());
    while started.elapsed() < Duration::from_secs(3) {
        while audio.pop().is_ok() {}
        let (policy, pri) = sched(thread);
        readings += 1;
        if policy == POLICY_TIMESHARE || pri < raised() {
            lower.push(pri);
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    shared.quit.store(true, std::sync::atomic::Ordering::Relaxed);
    t.join().unwrap();
    assert!(shared.view.lock().unwrap().booted);
    assert!(lower.is_empty(), "demoted in {} of {readings} readings, as low as {}", lower.len(), lower.iter().min().unwrap());
}
