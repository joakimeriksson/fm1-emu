//! Many copies of the plugin in one host: half of the CPU's threads at most run above the window
//! (its own process: the count is the whole process's).
#![cfg(target_os = "macos")]

use fm1_plugin::engine::{self, Cmd, Shared, View};
use std::os::unix::thread::JoinHandleExt;
use std::sync::{atomic::Ordering, mpsc, Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

extern "C" {
    fn pthread_mach_thread_np(thread: usize) -> u32;
    fn thread_policy_get(thread: u32, flavor: u32, info: *mut i32, count: *mut u32, get_default: *mut i32) -> i32;
}

const THREAD_PRECEDENCE_POLICY: u32 = 3;

struct Copy {
    shared: Arc<Shared>,
    thread: JoinHandle<()>,
    audio: rtrb::Consumer<[f32; 2]>,
    _cmds: mpsc::Sender<Cmd>,
}

impl Copy {
    fn start() -> Copy {
        let shared = Arc::new(Shared {
            view: Mutex::new(View { lcd: vec![0; 240 * 240], leds: [0.0; 41], pads: [0; 16], board: fm1_soc::Board::Fm1, booted: false, halted: false, speed: 0.0, starved: 0, late: 0 }),
            quit: Default::default(),
        });
        let (cmds, rx) = mpsc::channel();
        let (_midi, midi_rx) = rtrb::RingBuffer::new(64);
        let (audio_tx, audio) = rtrb::RingBuffer::new(16384);
        let sh = shared.clone();
        let thread = std::thread::spawn(move || engine::run(sh, Arc::new(fm1_plugin::Fm1Params::default()), rx, midi_rx, audio_tx));
        Copy { shared, thread, audio, _cmds: cmds }
    }

    fn raised(&self) -> bool {
        let (mut value, mut count, mut default) = (0, 1, 0);
        // SAFETY: one integer_t, as the count says; the thread is not joined yet
        let r = unsafe { thread_policy_get(pthread_mach_thread_np(self.thread.as_pthread_t()), THREAD_PRECEDENCE_POLICY, &mut value, &mut count, &mut default) };
        assert_eq!(r, 0, "thread_policy_get");
        value > 0
    }

    fn stop(self) {
        self.shared.quit.store(true, Ordering::Relaxed);
        self.thread.join().unwrap();
    }
}

fn wait(what: &str, mut done: impl FnMut() -> bool) {
    let started = Instant::now();
    while !done() {
        assert!(started.elapsed() < Duration::from_secs(5), "{what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn many_copies_leave_half_of_the_cpu_to_the_window() {
    let most = (std::thread::available_parallelism().unwrap().get() / 2).max(1);
    let mut copies: Vec<Copy> = (0..most + 2).map(|_| Copy::start()).collect();
    // a thread's first silence comes after it could have been raised
    wait("no silence from a machine's thread", || copies.iter().all(|c| c.audio.slots() > 0));
    let raised = |copies: &[Copy]| copies.iter().filter(|c| c.raised()).count();
    assert_eq!(raised(&copies), most);
    // a copy the host removes leaves its place to one that had none
    let gone = copies.iter().position(Copy::raised).unwrap();
    copies.remove(gone).stop();
    wait("no other copy took the place", || raised(&copies) == most);
    copies.into_iter().for_each(Copy::stop);
}
