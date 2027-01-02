//! FM1_NO_PRIORITY leaves the machine's thread at the priority of any other (its own process:
//! the variable is the whole process's).
#![cfg(target_os = "macos")]

use fm1_plugin::engine::{self, Shared, View};
use std::os::unix::thread::JoinHandleExt;
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

extern "C" {
    fn pthread_mach_thread_np(thread: usize) -> u32;
    fn thread_policy_get(thread: u32, flavor: u32, info: *mut i32, count: *mut u32, get_default: *mut i32) -> i32;
}

const THREAD_EXTENDED_POLICY: u32 = 1;
const THREAD_PRECEDENCE_POLICY: u32 = 3;

fn policy(thread: usize, flavor: u32) -> i32 {
    let (mut value, mut count, mut default) = (0, 1, 0);
    // SAFETY: one integer_t, as the count says; the thread is not joined yet
    let r = unsafe { thread_policy_get(pthread_mach_thread_np(thread), flavor, &mut value, &mut count, &mut default) };
    assert_eq!(r, 0, "thread_policy_get");
    value
}

#[test]
fn fm1_no_priority_leaves_the_machines_thread_as_any_other() {
    std::env::set_var("FM1_NO_PRIORITY", "1");
    let shared = Arc::new(Shared {
        view: Mutex::new(View { lcd: vec![0; 240 * 240], leds: [0.0; 41], pads: [0; 16], board: fm1_soc::Board::Fm1, booted: false, halted: false, speed: 0.0, starved: 0, late: 0 }),
        quit: Default::default(),
    });
    let (_tx, rx) = mpsc::channel();
    let (_midi, midi_rx) = rtrb::RingBuffer::new(64);
    let (audio_tx, audio) = rtrb::RingBuffer::new(16384);
    let sh = shared.clone();
    let t = std::thread::spawn(move || engine::run(sh, Arc::new(fm1_plugin::Fm1Params::default()), rx, midi_rx, audio_tx));
    let thread = t.as_pthread_t() as usize;
    // its first silence comes after the priority would have been set
    let started = Instant::now();
    while audio.slots() == 0 {
        assert!(started.elapsed() < Duration::from_secs(5), "no silence from the machine's thread");
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(policy(thread, THREAD_PRECEDENCE_POLICY), 0);
    assert_eq!(policy(thread, THREAD_EXTENDED_POLICY), 1, "not timeshare");
    shared.quit.store(true, std::sync::atomic::Ordering::Relaxed);
    t.join().unwrap();
}
