use std::{env, path::{Path, PathBuf}, process::Command};

/// What the driver was written against. It uses the compiler's internals.
const TOOLCHAIN: &str = "nightly-2026-12-29";
const VERSION: &str = "rustc 1.103.0-nightly (543beefeb 2026-12-28)";

fn main() {
    println!("cargo:rerun-if-changed=src/loader.c");
    println!("cargo:rerun-if-env-changed=RUSTUP_TOOLCHAIN");
    println!("cargo:rerun-if-env-changed=FASTER_ANY_NIGHTLY");
    if env::var("TARGET").unwrap() != "x86_64-unknown-linux-gnu" {
        fail("cargo-faster only works on x86-64 Linux (glibc) so far");
    }
    let out = PathBuf::from(env::var("OUT_DIR").unwrap());
    // The loader is preloaded into patched test binaries.
    let so = out.join("loader.so");
    let ok = Command::new("cc")
        .args(["-O2", "-Wall", "-Werror", "-shared", "-fPIC", "-o"])
        .arg(&so)
        .args(["src/loader.c", "-ldl"])
        .status()
        .expect("running cc")
        .success();
    assert!(ok, "could not compile src/loader.c");
    // The driver links against the compiler's own shared library.
    let rustc = env::var("RUSTC").unwrap();
    let get = |a: &[&str]| {
        String::from_utf8(Command::new(&rustc).args(a).output().unwrap().stdout).unwrap().trim().to_string()
    };
    let (sysroot, version) = (get(&["--print", "sysroot"]), get(&["--version"]));
    if version != VERSION && env::var_os("FASTER_ANY_NIGHTLY").is_none() {
        fail(&format!(
            "cargo-faster must be built with {TOOLCHAIN}, not with {version}. Your projects are not affected by this.\n\
             Install it from inside its own directory: cargo install --path . --locked"
        ));
    }
    if !Path::new(&sysroot).join("lib/rustlib/x86_64-unknown-linux-gnu/lib").read_dir().is_ok_and(|mut d| {
        d.any(|f| f.is_ok_and(|f| f.file_name().to_string_lossy().starts_with("librustc_driver")))
    }) {
        fail(&format!("the compiler's own libraries are missing:\nrustup component add rustc-dev llvm-tools rust-src --toolchain {TOOLCHAIN}"));
    }
    println!("cargo:rustc-link-arg-bin=faster-rustc=-Wl,-rpath,{sysroot}/lib");
    println!("cargo:rustc-env=FASTER_SYSROOT={sysroot}");
    println!("cargo:rustc-env=FASTER_RUSTC_VERSION={version}");
}

fn fail(why: &str) -> ! {
    eprintln!("\n{why}\n");
    std::process::exit(1)
}
