//! End-to-end tests, which require binsec.

use std::sync::{Mutex, MutexGuard};

mod common;
use common::{cargo_checkct, edit_driver, fixture, init};

/// Each test already builds and verifies drivers in parallel, so run them one at a time
/// to avoid exhausting the memory of the machine.
fn serialize() -> MutexGuard<'static, ()> {
    static LOCK: Mutex<()> = Mutex::new(());
    LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

/// Add `target` to the targets of the checkct workspace of `lib`.
fn add_target(lib: &std::path::Path, target: &str) {
    let path = lib.join("checkct/.cargo/config.toml");
    let mut config: toml::Table = std::fs::read_to_string(&path).unwrap().parse().unwrap();
    config["build"]["target"]
        .as_array_mut()
        .unwrap()
        .push(target.into());
    std::fs::write(path, config.to_string()).unwrap();
}

fn run(lib: &std::path::Path, args: &[&str]) -> (bool, String) {
    let output = cargo_checkct()
        .arg("run")
        .arg("--dir")
        .arg(lib)
        .arg("--timeout=60")
        .args(args)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    println!("{stdout}");
    eprintln!("{}", String::from_utf8_lossy(&output.stderr));
    (output.status.success(), stdout)
}

#[test]
fn subtle() {
    let _guard = serialize();
    let (_tmp, lib) = fixture("subtle_eq");
    init(
        &lib,
        r#"use subtle_eq::ConstantTimeEq;
    let mut left = [0u8; 8];
    let mut right = [0x42u8; 8];
    PrivateRng.fill_bytes(&mut left);
    PublicRng.fill_bytes(&mut right);
    core::hint::black_box(left.ct_eq(&right));
    // Large enough to be zeroed by memset, which uses `rep stos` on x86_64
    let mut buffer = [0u8; 4096];
    core::hint::black_box(&mut buffer);"#,
    );

    let (success, stdout) = run(&lib, &[]);
    assert!(success);
    assert!(stdout.contains("SECURE"));
    assert!(!stdout.contains("INSECURE"));
}

#[test]
fn vulnerable() {
    let _guard = serialize();
    let (_tmp, lib) = fixture("vulnerable_eq");
    init(
        &lib,
        r#"use vulnerable_eq::eq;
    let mut left = [0u8; 32];
    let mut right = [0u8; 32];
    PrivateRng.fill_bytes(&mut left);
    PublicRng.fill_bytes(&mut right);
    core::hint::black_box(eq(&left, &right));"#,
    );
    // A second, secure, entrypoint in the same driver, with a panic path that only depends on
    // public values
    edit_driver(&lib, "driver", |driver| {
        driver
            + r#"
#[checkct]
pub fn checkct_xor() {
    assert!(PublicRng.next_u32() != 0);
    #[cfg(all(target_arch = "aarch64", target_os = "linux"))]
    assert!(getauxval(16) == 0);
    core::hint::black_box(PrivateRng.next_u64() ^ PublicRng.next_u64());
}

// Runtime CPU feature detection, as done by the cpufeatures crate through the libc crate
#[cfg(all(target_arch = "aarch64", target_os = "linux"))]
#[link(name = "c")]
unsafe extern "C" {
    safe fn getauxval(kind: core::ffi::c_ulong) -> core::ffi::c_ulong;
}

// Branches on the flags of the comparison of `saved`, which are saved and restored around
// the comparison of `clobber`, as LLVM does in carry chains
#[cfg(target_arch = "aarch64")]
fn branch_on_saved_flags(saved: u64, clobber: u64) {
    unsafe {
        core::arch::asm!(
            "cmp {saved}, #0",
            "mrs {flags}, nzcv",
            "cmp {clobber}, #0",
            "msr nzcv, {flags}",
            "b.eq 2f",
            "nop",
            "2:",
            saved = in(reg) saved,
            clobber = in(reg) clobber,
            flags = out(reg) _,
            options(nomem, nostack),
        );
    }
}

#[cfg(target_arch = "aarch64")]
#[checkct]
pub fn checkct_public_flags() {
    branch_on_saved_flags(PublicRng.next_u64(), PrivateRng.next_u64());
}

#[cfg(target_arch = "aarch64")]
#[checkct]
pub fn checkct_secret_flags() {
    branch_on_saved_flags(PrivateRng.next_u64(), PublicRng.next_u64());
}
"#
    });
    // The template configures this target, but does not build it by default
    add_target(&lib, "aarch64-unknown-linux-gnu");

    let (success, stdout) = run(&lib, &[]);
    assert!(!success);
    assert!(stdout.contains("INSECURE"));
    let summary = stdout.split("Summary:").nth(1).unwrap();
    for target in [
        "thumbv7em-none-eabihf",
        "riscv32imac-unknown-none-elf",
        "riscv64gc-unknown-none-elf",
        "x86_64-unknown-linux-gnu",
        "aarch64-unknown-none",
        "aarch64-unknown-linux-gnu",
    ] {
        let entrypoint_status = |entrypoint: &str| {
            summary
                .lines()
                .find(|line| line.contains(target) && line.contains(entrypoint))
                .and_then(|line| line.split_whitespace().last())
                .map(str::to_owned)
        };
        assert_eq!(
            entrypoint_status("driver::driver::checkct ").as_deref(),
            Some("insecure"),
            "{target}"
        );
        assert_eq!(
            entrypoint_status("driver::driver::checkct_xor").as_deref(),
            Some("secure"),
            "{target}"
        );
        if target.starts_with("aarch64") {
            assert_eq!(
                entrypoint_status("driver::driver::checkct_public_flags").as_deref(),
                Some("secure"),
                "{target}"
            );
            assert_eq!(
                entrypoint_status("driver::driver::checkct_secret_flags").as_deref(),
                Some("insecure"),
                "{target}"
            );
        }
    }
}

#[test]
fn secret_division() {
    let _guard = serialize();
    let (_tmp, lib) = fixture("secret_division");
    init(
        &lib,
        r#"core::hint::black_box(secret_division::div(PublicRng.next_u32(), PrivateRng.next_u32()));"#,
    );

    // Divisions are not checked by default
    let (success, stdout) = run(&lib, &[]);
    assert!(success);
    assert!(!stdout.contains("INSECURE"));

    let (success, stdout) = run(&lib, &["--checks=control-flow,memory-access,divisor"]);
    assert!(!success);
    assert!(stdout.contains("INSECURE"));
}
