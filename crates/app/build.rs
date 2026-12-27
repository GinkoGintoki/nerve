fn main() {
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("macos") {
        return;
    }
    // libwebrtc ships Objective-C categories in a static library; without
    // -ObjC the linker drops them and the app crashes on first use.
    println!("cargo:rustc-link-arg=-ObjC");
    // Screen capture uses Swift, whose runtime is part of macOS.
    println!("cargo:rustc-link-arg=-Wl,-rpath,/usr/lib/swift");
    // macOS kills programs that open the microphone without saying why. The
    // app isn't a bundle, so its Info.plist travels inside the executable.
    let plist = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("macos/Info.plist");
    println!("cargo:rerun-if-changed={}", plist.display());
    println!(
        "cargo:rustc-link-arg-bins=-Wl,-sectcreate,__TEXT,__info_plist,{}",
        plist.display()
    );
}
