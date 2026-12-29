use std::env;
use std::path::PathBuf;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=shim/wt_shim.c");
    println!("cargo:rerun-if-changed=shim/wt_trampoline.c");

    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR not set"));
    let target_os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_else(|_| "macos".to_string());
    let target_arch = env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_else(|_| "aarch64".to_string());

    let shim_filename = if target_os == "macos" {
        "libwt_shim.dylib"
    } else {
        "libwt_shim.so"
    };
    let shim_out = out_dir.join(shim_filename);
    let tramp_out = out_dir.join("wt-trampoline");

    let cc = env::var("CC").unwrap_or_else(|_| "cc".to_string());

    // On macOS, emit a universal (arm64 + x86_64) shim & trampoline so cross-compiling
    // x86_64-apple-darwin on an arm64 runner works AND Rosetta binaries stay shimmed.
    let macos_arch_flags: &[&str] = if target_os == "macos" {
        &["-arch", "arm64", "-arch", "x86_64"]
    } else {
        let _ = &target_arch;
        &[]
    };

    // Build libwt_shim.{dylib,so}
    let mut shim_cmd = Command::new(&cc);
    shim_cmd.args(["-O2", "-Wall", "-Wextra", "-fPIC"]);
    shim_cmd.args(macos_arch_flags);
    if target_os == "macos" {
        shim_cmd.arg("-dynamiclib");
    } else {
        shim_cmd.arg("-shared");
    }
    shim_cmd.arg("shim/wt_shim.c").arg("-o").arg(&shim_out);
    if target_os != "macos" {
        shim_cmd.arg("-ldl");
    }

    let status = shim_cmd
        .status()
        .expect("failed to invoke C compiler for wt_shim.c");
    assert!(status.success(), "failed to compile shim/wt_shim.c");

    // Build wt-trampoline
    let mut tramp_cmd = Command::new(&cc);
    tramp_cmd.args(["-O2", "-Wall", "-Wextra"]);
    tramp_cmd.args(macos_arch_flags);
    tramp_cmd.args(["shim/wt_trampoline.c", "-o"]).arg(&tramp_out);
    let status = tramp_cmd
        .status()
        .expect("failed to invoke C compiler for wt_trampoline.c");
    assert!(status.success(), "failed to compile shim/wt_trampoline.c");

    println!(
        "cargo:rustc-env=WT_SHIM_EMBED_PATH={}",
        shim_out.display()
    );
    println!(
        "cargo:rustc-env=WT_TRAMPOLINE_EMBED_PATH={}",
        tramp_out.display()
    );
}
