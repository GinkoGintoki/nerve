use std::path::PathBuf;
use std::process::Command;

fn main() {
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("macos") {
        return;
    }
    // libwebrtc ships Objective-C categories in a static library; without
    // -ObjC the linker drops them and the app crashes on first use.
    println!("cargo:rustc-link-arg=-ObjC");

    // screencapturekit's Swift bridge needs the Swift compatibility
    // libraries. Its build script only looks inside a full Xcode toolchain,
    // so add the folder next to whichever swiftc is active (this also covers
    // machines with only the Command Line Tools).
    let swiftc = Command::new("xcrun")
        .args(["--find", "swiftc"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| PathBuf::from(String::from_utf8_lossy(&o.stdout).trim()));
    if let Some(lib) = swiftc
        .as_deref()
        .and_then(|p| p.parent()?.parent().map(|usr| usr.join("lib/swift/macosx")))
        .filter(|p| p.is_dir())
    {
        println!("cargo:rustc-link-search=native={}", lib.display());
    }
    // The Swift runtime itself is part of macOS.
    println!("cargo:rustc-link-arg=-Wl,-rpath,/usr/lib/swift");
}
