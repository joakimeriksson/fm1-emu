// `native_jit`: the hosts the block compiler emits native code for (src/jit.rs): AArch64 on
// macOS, Linux and Android, x86-64 on macOS, Linux, Android and Windows.
fn main() {
    warm_build();
    println!("cargo::rustc-check-cfg=cfg(native_jit)");
    let arch = std::env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_default();
    let os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    if matches!((arch.as_str(), os.as_str()), ("aarch64", "macos" | "linux" | "android") | ("x86_64", "linux" | "android" | "windows" | "macos")) {
        println!("cargo::rustc-cfg=native_jit");
    }
}

// FM1_WARM_BUILD: the build a warm list belongs to (`warm::build_id`): FNV-1a over the
// sources of fm1-isa, fm1-core and fm1-soc, file by file in name order. What the block builder and
// the JIT make of guest code is a function of these (and the guest's bytes); the port's own source
// and the compiler's flags do not change it.
fn warm_build() {
    let dir = std::path::PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    let mut files = Vec::new();
    for c in ["fm1-isa", "fm1-core", "fm1-soc"] {
        let src = dir.join("..").join(c).join("src");
        println!("cargo::rerun-if-changed={}", src.display());
        let mut stack = vec![src];
        while let Some(d) = stack.pop() {
            let Ok(rd) = std::fs::read_dir(&d) else { continue };
            for e in rd.flatten() {
                let p = e.path();
                if p.is_dir() {
                    println!("cargo::rerun-if-changed={}", p.display());
                    stack.push(p);
                } else if p.extension().is_some_and(|x| x == "rs") {
                    println!("cargo::rerun-if-changed={}", p.display());
                    files.push((format!("{c}/{}", p.strip_prefix(dir.join("..").join(c)).unwrap().display()), p));
                }
            }
        }
    }
    files.sort();
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    for (name, p) in &files {
        for b in name.bytes().chain(std::fs::read(p).unwrap_or_default()) {
            h = (h ^ b as u64).wrapping_mul(0x100_0000_01b3);
        }
    }
    println!("cargo::rustc-env=FM1_WARM_BUILD={h:016x}");
}
