use std::path::PathBuf;
use std::process::Command;

fn main() {
    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    if target_os != "macos" {
        return;
    }

    let manifest_dir = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    let macos_pkg = manifest_dir.join("../../apps/macos");
    let profile = std::env::var("PROFILE").unwrap_or_else(|_| "debug".into());
    let swift_cfg = if profile == "release" {
        "release"
    } else {
        "debug"
    };

    // Swift builds for this Mac unless told otherwise, but the app may target the other architecture.
    let target_arch = std::env::var("CARGO_CFG_TARGET_ARCH").unwrap();
    let swift_arch = match target_arch.as_str() {
        "aarch64" => "arm64",
        other => other,
    };

    println!(
        "cargo:rerun-if-changed={}",
        macos_pkg.join("Package.swift").display()
    );
    println!(
        "cargo:rerun-if-changed={}",
        macos_pkg.join("Sources").display()
    );
    // The pasteboard code is shared with the bridge.
    println!(
        "cargo:rerun-if-changed={}",
        macos_pkg
            .join("../../bridges/macos-host/Sources/OpenuuPasteboard")
            .display()
    );

    let build_status = Command::new("swift")
        .arg("build")
        .arg("--package-path")
        .arg(&macos_pkg)
        .arg("-c")
        .arg(swift_cfg)
        .arg("--arch")
        .arg(swift_arch)
        .arg("--product")
        .arg("OpenuuMacBridge")
        .status()
        .expect("failed to execute swift build for OpenuuMacBridge");
    assert!(
        build_status.success(),
        "swift build OpenuuMacBridge failed with {build_status}"
    );

    let bin_out = Command::new("swift")
        .arg("build")
        .arg("--package-path")
        .arg(&macos_pkg)
        .arg("-c")
        .arg(swift_cfg)
        .arg("--arch")
        .arg(swift_arch)
        .arg("--show-bin-path")
        .output()
        .expect("failed to query swift bin path");
    assert!(bin_out.status.success(), "swift --show-bin-path failed");
    let bin_dir = String::from_utf8_lossy(&bin_out.stdout).trim().to_string();

    println!("cargo:rustc-link-search=native={bin_dir}");
    println!("cargo:rustc-link-lib=static=OpenuuMacBridge");
    println!("cargo:rustc-link-search=native=/usr/lib/swift");
    println!("cargo:rustc-link-arg=-Wl,-rpath,/usr/lib/swift");

    for fw in [
        "AppKit",
        "ApplicationServices",
        "AuthenticationServices",
        "CoreGraphics",
        "AVFoundation",
        "CoreMedia",
        "CoreVideo",
        "LocalAuthentication",
        "Security",
    ] {
        println!("cargo:rustc-link-lib=framework={fw}");
    }
}
