use std::process::Command;
fn main() {
    let dir = std::env::var("CARGO_MANIFEST_DIR").unwrap();
    let out = std::env::var("OUT_DIR").unwrap();
    println!("cargo:rustc-link-arg=-T{dir}/linker.ld");
    println!("cargo:rustc-link-arg=-znoexecstack");
    println!("cargo:rerun-if-changed={dir}/linker.ld");
    for f in ["vdso.rs", "vdso.lds", "link.ld", "build.sh"] { println!("cargo:rerun-if-changed={dir}/../vdso/{f}"); }
    let st = Command::new("sh").arg(format!("{dir}/../vdso/build.sh")).arg(format!("{out}/vdso.so"))
        .env_remove("RUSTFLAGS").env_remove("CARGO_ENCODED_RUSTFLAGS").status().expect("vdso build");
    assert!(st.success(), "vdso build failed");
    if std::env::var("CARGO_FEATURE_NVIDIA").is_ok() { nvidia(&dir, &out); }
    if std::env::var("CARGO_FEATURE_NVDRIVER").is_ok() { nvdriver(&dir, &out); }
}

/// Compile nvdriver's nv-rs-abi and nv-rs-core (#![no_std], no dependencies)
/// into OUT_DIR as rlibs, with the rustc, target and codegen flags of the
/// kernel itself; the kernel finds them through `extern crate`. A Cargo path
/// dependency would make every build require build/nvdriver.
fn nvdriver(dir: &str, out: &str) {
    let src = format!("{dir}/../build/nvdriver/src");
    assert!(std::path::Path::new(&src).exists(), "{src} missing: run scripts/fetch-nvdriver.sh");
    println!("cargo:rerun-if-changed={src}/common/abi/src");
    println!("cargo:rerun-if-changed={src}/nvidia/src");
    let rustc = std::env::var("RUSTC").unwrap();
    let target = std::env::var("TARGET").unwrap();
    let flags = std::env::var("CARGO_ENCODED_RUSTFLAGS").unwrap_or_default();
    for (name, root, ext) in [("nv_rs_abi", "common/abi/src/lib.rs", None), ("nv_rs_core", "nvidia/src/lib.rs", Some("nv_rs_abi"))] {
        let mut c = Command::new(&rustc);
        c.args(["--edition", "2024", "--crate-type", "rlib", "--crate-name", name, "--target", &target])
            // nvdriver's release profile: opt-level 2, overflow checks on, panic=abort
            .args(["-C", "opt-level=2", "-C", "overflow-checks=on", "-C", "panic=abort", "--cap-lints", "allow"])
            .args(flags.split('\x1f').filter(|f| !f.is_empty()))
            .args(["--out-dir", out, "-L", &format!("dependency={out}")])
            .arg(format!("{src}/{root}"))
            .env_remove("CARGO_ENCODED_RUSTFLAGS");
        if let Some(e) = ext { c.args(["--extern", &format!("{e}={out}/lib{e}.rlib")]); }
        assert!(c.status().expect("rustc for nvdriver").success(), "nvdriver: {name} failed to compile");
    }
    println!("cargo:rustc-link-search=crate={out}");
}

/// Link nv-kernel.o and generate a weak stub for every symbol it imports;
/// ferrite's real implementations (strong symbols) replace the stubs.
fn nvidia(dir: &str, out: &str) {
    let obj = format!("{dir}/../build/nvidia/src/src/nvidia/_out/Linux_x86_64/nv-kernel.o");
    assert!(std::path::Path::new(&obj).exists(), "{obj} missing: run scripts/fetch-nvidia.sh and build it");
    println!("cargo:rerun-if-changed={obj}");
    println!("cargo:rustc-link-arg={obj}");
    let nm = Command::new("nm").args(["-u", &obj]).output().expect("nm");
    let mut s = String::from(".text\n");
    for (i, line) in String::from_utf8_lossy(&nm.stdout).lines().enumerate() {
        let sym = line.split_whitespace().last().unwrap_or("");
        if sym.is_empty() || sym.starts_with("__x86_indirect_thunk_") { continue }
        s += &format!(".weak {sym}\n.type {sym},@function\n{sym}:\n  lea .Lnvname{i}(%rip), %rdi\n  jmp nv_missing\n");
        s += &format!(".section .rodata\n.Lnvname{i}: .asciz \"{sym}\"\n.text\n");
    }
    std::fs::write(format!("{out}/nv_stubs.s"), s).unwrap();

    // Struct layouts from NVIDIA's own headers (see src/nvidia/layout.c).
    let inc = format!("{dir}/../build/nvidia/src/kernel-open/common/inc");
    let probe = format!("{out}/nv_layout_probe");
    println!("cargo:rerun-if-changed={dir}/src/nvidia/layout.c");
    let cc = std::env::var("HOST_CC").unwrap_or_else(|_| "cc".into());
    let st = Command::new(&cc).args(["-DNVRM", "-DNV_DRM_FREEBSD_LKPI", "-DNVCPU_X86_64", "-I", &inc, "-o", &probe])
        .arg(format!("{dir}/src/nvidia/layout.c")).env_remove("CFLAGS").status().expect("host cc for nvidia/layout.c");
    assert!(st.success(), "nvidia/layout.c failed to compile");
    let o = Command::new(&probe).output().expect("run nv_layout_probe");
    assert!(o.status.success());
    std::fs::write(format!("{out}/nv_layout.rs"), o.stdout).unwrap();
}
