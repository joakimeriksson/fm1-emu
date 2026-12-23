//! USB host: disk-image fixture tests.
//!
//! Verifies create_test_disk.sh produces deterministic FAT16/FAT32 images with the
//! expected hashes and file contents. No firmware or fm1-live binary needed.
//!
//! ```sh
//! cargo test -p fm1-soc --test usb_host
//! ```
//!
//! TODO: guest acceptance tests need an externally published filebrowser firmware
//! and a manifest with known RAM result addresses. When available, add a second test
//! file `tests/usb_guest.rs` gated on FM1_USB_GUEST_MANIFEST.

use std::path::{Path, PathBuf};
use std::process::Command;

const GENERATOR: &str =
    concat!(env!("CARGO_MANIFEST_DIR"), "/../../tools/usb-host/create_test_disk.sh");

const HASH_FAT16: &str = "d6905b1fb469f20326e4f26d0cfe055da95cfc7a0142c2488e7cf8dfdca5d349";
const HASH_FAT32: &str = "193db175e07317ec1a578e0ed4dd9ffc1b5827752b643bfd8566a56df94f4cdb";

fn scratch(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("fm1-usb-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn sha256_hex(path: &Path) -> String {
    let out = Command::new("sha256sum").arg(path).output().unwrap();
    assert!(out.status.success());
    String::from_utf8(out.stdout).unwrap().split_whitespace().next().unwrap().to_string()
}

fn mtype_read(image: &Path, name: &str) -> Vec<u8> {
    let out = Command::new("mtype")
        .args(["-i", image.to_str().unwrap(), &format!("::{name}")])
        .output()
        .unwrap();
    assert!(out.status.success(), "mtype {name}: {}", String::from_utf8_lossy(&out.stderr));
    out.stdout
}

#[test]
fn reproducible_images_and_contents() {
    let dir = scratch("fixture");
    for (fat, expected) in [(16u8, HASH_FAT16), (32, HASH_FAT32)] {
        for suffix in ["a", "b"] {
            let image = dir.join(format!("fat{fat}-{suffix}.img"));
            let out = Command::new("sh")
                .args([GENERATOR, image.to_str().unwrap(), &fat.to_string()])
                .output()
                .unwrap();
            assert!(out.status.success());
            assert_eq!(sha256_hex(&image), expected, "FAT{fat} image {suffix}");
        }

        let image = dir.join(format!("fat{fat}-b.img"));
        for (name, size) in [("README.TXT", 233), ("PRESETS.TXT", 606),
                             ("SETLIST.CSV", 229), ("PATTERN.BIN", 17033)] {
            let data = mtype_read(&image, name);
            assert_eq!(data.len(), size, "{name}");
            if name == "PATTERN.BIN" {
                let pattern: Vec<u8> =
                    (0..size).map(|i| ((i * 17 + (i >> 9) * 31) & 255) as u8).collect();
                assert_eq!(data, pattern);
            }
        }

        let out = Command::new("sh")
            .args([GENERATOR, image.to_str().unwrap(), &fat.to_string()])
            .output()
            .unwrap();
        assert!(!out.status.success(), "must refuse to overwrite");
        assert_eq!(sha256_hex(&image), expected, "must not corrupt after failed overwrite");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn generator_rejects_bad_arguments() {
    for args in [vec![] as Vec<&str>, vec!["unused.img", "12"]] {
        let out = Command::new("sh").arg(GENERATOR).args(&args).output().unwrap();
        assert!(!out.status.success());
    }
}
