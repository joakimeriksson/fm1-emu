//! How often the plugin's audio comes late on macOS (tools/plugin_late.sh runs it).
//!
//! `late FIRMWARE.fwsc SECONDS INSTANCES`: each instance is the machine's thread as the plugin
//! runs it (engine::run, 240 MHz) and a host's audio thread, real-time as a DAW's is, that takes
//! a 512-frame block when it is due and counts the frames the ring did not have. Beside them, a
//! window's thread (user-interactive, as a host's window is) draws for 3 ms at 60 Hz and counts
//! how late it got to each frame. The first 2 s are the boot's and do not count.

#[cfg(target_os = "macos")]
fn main() {
    mac::main()
}

#[cfg(not(target_os = "macos"))]
fn main() {
    eprintln!("macOS only");
}

#[cfg(target_os = "macos")]
mod mac {
    use fm1_plugin::engine::{self, Cmd, Shared, View};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{mpsc, Arc, Mutex};
    use std::time::{Duration, Instant};

    const BLOCK: usize = 512;
    const WARM: Duration = Duration::from_secs(2);

    #[repr(C)]
    struct TimeConstraint {
        period: u32,
        computation: u32,
        constraint: u32,
        preemptible: i32,
    }

    #[repr(C)]
    struct Timebase {
        numer: u32,
        denom: u32,
    }

    extern "C" {
        fn pthread_self() -> usize;
        fn pthread_mach_thread_np(thread: usize) -> u32;
        fn thread_policy_set(thread: u32, flavor: u32, info: *const TimeConstraint, count: u32) -> i32;
        fn pthread_set_qos_class_self_np(qos: u32, relative: i32) -> i32;
        fn mach_timebase_info(info: *mut Timebase) -> i32;
    }

    /// The calling thread real-time, as a host's audio thread: due every `period`, done in 1 ms.
    fn real_time(period: Duration) {
        const THREAD_TIME_CONSTRAINT_POLICY: u32 = 2;
        let mut tb = Timebase { numer: 1, denom: 1 };
        // SAFETY: plain calls on the current thread; the policy is the 4 words the count says
        let r = unsafe {
            mach_timebase_info(&mut tb);
            let ticks = |d: Duration| (d.as_nanos() as u64 * tb.denom as u64 / tb.numer as u64) as u32;
            let p = TimeConstraint { period: ticks(period), computation: ticks(Duration::from_millis(1)), constraint: ticks(period), preemptible: 1 };
            thread_policy_set(pthread_mach_thread_np(pthread_self()), THREAD_TIME_CONSTRAINT_POLICY, &p, 4)
        };
        assert_eq!(r, 0, "a real-time audio thread");
    }

    fn sleep_until(t: Instant) {
        if let Some(d) = t.checked_duration_since(Instant::now()) {
            std::thread::sleep(d);
        }
    }

    /// The host's audio thread: the frames missing in each second.
    fn host(mut audio: rtrb::Consumer<[f32; 2]>, secs: u64) -> Vec<u64> {
        let period = Duration::from_secs_f64(BLOCK as f64 / 44_100.0);
        real_time(period);
        let (start, mut next, mut missing) = (Instant::now(), Instant::now(), vec![0; secs as usize]);
        loop {
            next += period;
            sleep_until(next);
            let s = (next - start).as_secs();
            if s >= secs {
                return missing;
            }
            let take = audio.slots().min(BLOCK);
            audio.read_chunk(take).unwrap().commit_all();
            missing[s as usize] += (BLOCK - take) as u64;
        }
    }

    /// The window's thread: how late it got to each of its frames.
    fn window(stop: Arc<AtomicBool>) -> Vec<Duration> {
        const QOS_CLASS_USER_INTERACTIVE: u32 = 0x21;
        // SAFETY: a plain call on the current thread
        unsafe { pthread_set_qos_class_self_np(QOS_CLASS_USER_INTERACTIVE, 0) };
        let frame = Duration::from_secs_f64(1.0 / 60.0);
        let (start, mut next, mut late) = (Instant::now(), Instant::now(), Vec::new());
        while !stop.load(Ordering::Relaxed) {
            next += frame;
            sleep_until(next);
            let now = Instant::now();
            if now - start >= WARM {
                late.push(now - next);
            }
            while now.elapsed() < Duration::from_millis(3) {
                std::hint::spin_loop();
            }
            // a frame that came late is drawn and the next one is due a frame after it
            next = next.max(now);
        }
        late
    }

    pub fn main() {
        let args: Vec<String> = std::env::args().collect();
        let [_, fw, secs, instances] = &args[..] else {
            eprintln!("usage: late FIRMWARE.fwsc SECONDS INSTANCES");
            std::process::exit(2);
        };
        let pkg = Arc::new(std::fs::read(fw).unwrap_or_else(|e| panic!("{fw}: {e}")));
        let (secs, instances): (u64, usize) = (secs.parse().unwrap(), instances.parse().unwrap());
        let stop = Arc::new(AtomicBool::new(false));
        let win = { let stop = stop.clone(); std::thread::spawn(move || window(stop)) };
        let mut runs = Vec::new();
        for _ in 0..instances {
            let shared = Arc::new(Shared {
                view: Mutex::new(View { lcd: vec![0; 240 * 240], leds: [0.0; 41], pads: [0; 16], board: fm1_soc::Board::Fm1, booted: false, halted: false, speed: 0.0, starved: 0, late: 0 }),
                quit: Default::default(),
            });
            let (tx, rx) = mpsc::channel();
            let (midi, midi_rx) = rtrb::RingBuffer::new(64);
            let (audio_tx, audio) = rtrb::RingBuffer::new(16384);
            tx.send(Cmd::Block(BLOCK)).unwrap();
            tx.send(Cmd::Boot { pkg: pkg.clone(), sectors: Vec::new() }).unwrap();
            let sh = shared.clone();
            let machine = std::thread::spawn(move || engine::run(sh, Arc::new(fm1_plugin::Fm1Params::default()), rx, midi_rx, audio_tx));
            let host = std::thread::spawn(move || host(audio, secs));
            runs.push((shared, machine, host, tx, midi));
        }
        let (mut seconds, mut late_seconds, mut late_frames, mut speed) = (0, 0, 0, 0.0);
        for (shared, machine, host, ..) in runs {
            let missing = host.join().unwrap();
            speed += shared.view.lock().unwrap().speed / instances as f32;
            shared.quit.store(true, Ordering::Relaxed);
            machine.join().unwrap();
            for m in &missing[WARM.as_secs() as usize..] {
                seconds += 1;
                late_seconds += (*m > 0) as u64;
                late_frames += m;
            }
        }
        stop.store(true, Ordering::Relaxed);
        let mut late = win.join().unwrap();
        late.sort();
        let ms = |d: Duration| d.as_secs_f64() * 1000.0;
        let over = late.iter().filter(|d| **d > Duration::from_secs_f64(1.0 / 60.0)).count();
        println!(
            "late audio in {late_seconds} of {seconds} s ({late_frames} frames), could run {speed:.2}x real time; window: {} frames, {over} more than a frame late, median {:.1} ms, p99 {:.1} ms, worst {:.1} ms",
            late.len(),
            ms(late[late.len() / 2]),
            ms(late[late.len() * 99 / 100]),
            ms(*late.last().unwrap())
        );
    }
}
