//! Guest acceptance of the USB Ethernet adapter: modd firmware (modd_dev_network defconfig)
//! enumerates the CDC-ECM device, gets a DHCP lease, and resolves the weather host.
//!
//! Needs `FM1_MODD_BUILD` pointing at a modd build directory containing modd.fwsc and modd.map
//! (task build -- --defconfig modd_dev_network, with CONFIG_USB_NET_AUTO=y). Skipped without it.
//!
//! ```sh
//! FM1_MODD_BUILD=/path/to/modd/build cargo test -p fm1-live --test usb_ethernet_e2e
//! ```

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const RAM_BASE: u64 = 0x01C00000;
const LOG_LINE: usize = 48;

fn firmware() -> Option<(PathBuf, PathBuf)> {
    let build = PathBuf::from(std::env::var("FM1_MODD_BUILD").ok()?);
    let fwsc = build.join("modd.fwsc");
    let map = build.join("modd.map");
    if fwsc.is_file() && map.is_file() {
        Some((fwsc, map))
    } else {
        eprintln!("FM1_MODD_BUILD set but modd.fwsc / modd.map missing: skipped");
        None
    }
}

fn symbol(map_text: &str, name: &str) -> (u64, u64) {
    let bss = format!(r"\.bss\.{name}\s*\n\s*(0x[0-9a-fA-F]+)\s+(0x[0-9a-fA-F]+)");
    if let Some(caps) = regex_lite::Regex::new(&bss).unwrap().captures(map_text) {
        return (
            u64::from_str_radix(caps.get(1).unwrap().as_str().trim_start_matches("0x"), 16).unwrap(),
            u64::from_str_radix(caps.get(2).unwrap().as_str().trim_start_matches("0x"), 16).unwrap(),
        );
    }
    let common = format!(r"(?m)^\s*(0x[0-9a-fA-F]+)\s+{name}\s*$");
    let caps = regex_lite::Regex::new(&common)
        .unwrap()
        .captures(map_text)
        .unwrap_or_else(|| panic!("{name} not in modd.map"));
    (u64::from_str_radix(caps.get(1).unwrap().as_str().trim_start_matches("0x"), 16).unwrap(), 4)
}

fn guest_log(ram: &[u8], map_text: &str) -> Vec<(u32, String)> {
    let (buf, size) = symbol(map_text, "modd_log_buf");
    let (ts, _) = symbol(map_text, "modd_log_ts");
    let mut rows = Vec::new();
    for i in 0..(size as usize / LOG_LINE) {
        let at = (buf - RAM_BASE) as usize + i * LOG_LINE;
        let line = &ram[at..at + LOG_LINE];
        let end = line.iter().position(|&b| b == 0).unwrap_or(LOG_LINE);
        let text = String::from_utf8_lossy(&line[..end]).to_string();
        if !text.is_empty() {
            let t_at = (ts - RAM_BASE) as usize + i * 4;
            let t = u32::from_le_bytes(ram[t_at..t_at + 4].try_into().unwrap());
            rows.push((t, text));
        }
    }
    rows.sort_by_key(|&(t, _)| t);
    rows
}

fn run_guest(fwsc: &Path, ms: u32, internet: bool, interpreter: bool) -> (String, Vec<u8>) {
    let dir = tempfile::tempdir().unwrap();
    let ram_path = dir.path().join("ram.bin");
    let mut args = vec![
        "--fwsc".to_string(),
        fwsc.to_str().unwrap().to_string(),
        "--usb-mode".to_string(),
        "ethernet".to_string(),
        "--bench".to_string(),
        ms.to_string(),
    ];
    if internet {
        args.extend(["--net".to_string(), "internet".to_string()]);
    }
    let mut env: Vec<(String, String)> = std::env::vars()
        .filter(|(k, _)| !k.starts_with("FM1_"))
        .collect();
    env.push(("FM1_DUMPRAM".into(), ram_path.to_str().unwrap().into()));
    env.push(("FM1_NET_TRACE".into(), "1".into()));
    env.push(("FM1_BENCH_NOKEYS".into(), "1".into()));
    if interpreter {
        env.push(("FM1_NO_JIT".into(), "1".into()));
    }
    let out = Command::new(env!("CARGO_BIN_EXE_fm1-live"))
        .args(&args)
        .envs(env.iter().map(|(k, v)| (k.as_str(), v.as_str())))
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .expect("spawn fm1-live");
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();
    assert!(
        out.status.success(),
        "fm1-live exited {}: {}",
        out.status,
        &stderr[stderr.len().saturating_sub(4000)..]
    );
    let ram = std::fs::read(&ram_path).expect("RAM dump");
    (stderr, ram)
}

static ONE: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[test]
fn lease_and_lookup_over_the_adapter() {
    let Some((fwsc, map_path)) = firmware() else { return };
    let _lock = ONE.lock().unwrap_or_else(|e| e.into_inner());
    let map_text = std::fs::read_to_string(&map_path).unwrap();

    for interpreter in [false, true] {
        let label = if interpreter { "interpreter" } else { "JIT" };
        eprintln!("--- {label} ---");

        let (trace, ram) = run_guest(&fwsc, 20000, false, interpreter);

        // Subnet side: one DHCP lease, DNS lookup, TCP SYN refused (no --internet)
        assert_eq!(
            trace.matches("net: dhcp type 3 answered: 10.0.2.15").count(),
            1,
            "[{label}] expected exactly one DHCP ACK in trace:\n{trace}"
        );
        assert!(
            trace.contains(r#"net: dns "api.open-meteo.com" -> 10.0.2.100"#),
            "[{label}] DNS lookup missing:\n{trace}"
        );
        assert!(
            trace.contains(r#"net: tcp syn to Some(Name("api.open-meteo.com")):80 (nat: false)"#),
            "[{label}] TCP SYN missing:\n{trace}"
        );

        // Guest side: lwIP's default route holds the lease
        let (default_addr, _) = symbol(&map_text, "netif_default");
        let off = (default_addr - RAM_BASE) as usize;
        let netif = u32::from_le_bytes(ram[off..off + 4].try_into().unwrap());
        assert_ne!(netif, 0, "[{label}] no default route: the link never came up");

        let at = (netif as u64 - RAM_BASE) as usize + 4;
        assert_eq!(
            &ram[at..at + 12],
            &[10, 0, 2, 15, 255, 255, 255, 0, 10, 0, 2, 2],
            "[{label}] unexpected IP/mask/gw in netif"
        );

        let log: String = guest_log(&ram, &map_text)
            .iter()
            .map(|(_, line)| line.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(!log.contains("USB host: MSC fail"), "[{label}] MSC failure in log");
        assert!(!log.contains("OTG: host enum failed"), "[{label}] enum failure in log");
        assert!(!log.contains("ecm: set "), "[{label}] failed ECM request in log");
    }
}
