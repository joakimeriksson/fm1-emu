//! `fm1-live --usb --shot` with Felucca: the host enumerates it, and MIDI goes both ways over USB.
//! Felucca's endpoints have one cable each, as most devices': it is the one MIDI device it always
//! was, and a cable it does not have is no port (a device with several cables, a port each:
//! fm1_soc::usb's tests).
//! Needs reference/firmwares/felucca.fwsc (tools/fetch_firmwares.mjs felucca); skipped without it.

use std::process::Command;

const FWSC: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../reference/firmwares/felucca.fwsc");

/// A key played on the panel comes in over USB; of two messages sent, the one on cable 0 goes
/// out and the one on cable 1, which Felucca does not have, does not.
#[test]
fn a_device_with_one_cable_is_one_midi_device() {
    if !std::path::Path::new(FWSC).exists() {
        return eprintln!("no {FWSC}: skipped");
    }
    // (the shot's picture goes to work/ where it runs)
    let dir = std::env::temp_dir().join(format!("fm1-usb-e2e-{}", std::process::id()));
    std::fs::create_dir_all(dir.join("work")).unwrap();
    let run = Command::new(env!("CARGO_BIN_EXE_fm1-live"))
        .args(["--fwsc", FWSC, "--usb", "--shot", "1300"])
        .env("FM1_BENCH_KEYS", "900:C4,1000:C4^")
        .env("FM1_USB_SEND", "700:B0 01 40;800/1:B0 01 41")
        .current_dir(&dir)
        .output()
        .expect("run fm1-live");
    let _ = std::fs::remove_dir_all(&dir);
    let said = String::from_utf8_lossy(&run.stdout);
    let usb: Vec<&str> = said.lines().filter_map(|l| l.split_once(" ms] usb").map(|(_, what)| what)).collect();
    assert_eq!(usb, [
        r#": Configured { product: "Felucca", vid: 4617, pid: 1 }"#,
        " out: b0 01 40",
        " out/1: b0 01 41 (not sent: the device has no such cable)",
        " in:  90 3c 64",
        " in:  80 3c 00",
    ], "{said}");
    assert!(said.contains(" 1 packets out, 2 in"), "{said}");
}
