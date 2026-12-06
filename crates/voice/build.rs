fn main() {
    // libwebrtc ships Objective-C categories in a static library; without
    // -ObjC the linker drops them and the app crashes on first use. This
    // covers this crate's own tests; the app repeats it for itself, because
    // cargo doesn't pass link arguments on.
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos") {
        println!("cargo:rustc-link-arg=-ObjC");
    }
}
