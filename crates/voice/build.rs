fn main() {
    match std::env::var("CARGO_CFG_TARGET_OS").as_deref() {
        // libwebrtc ships Objective-C categories in a static library; without
        // -ObjC the linker drops them and the app crashes on first use. This
        // covers this crate's own tests; the app repeats it for itself,
        // because cargo doesn't pass link arguments on.
        Ok("macos") => {
            println!("cargo:rustc-link-arg=-ObjC");
            // nerve-capture uses Swift, whose runtime is part of macOS.
            println!("cargo:rustc-link-arg=-Wl,-rpath,/usr/lib/swift");
        }
        // Screen capture asks the desktop's portal for a screen through GIO
        // (D-Bus), which libwebrtc uses but leaves to its user to link.
        // Every Linux desktop has these; libraries, unlike link arguments,
        // do reach the programs using this crate.
        Ok("linux") => {
            for lib in ["gio-2.0", "gobject-2.0", "glib-2.0"] {
                println!("cargo:rustc-link-lib=dylib={lib}");
            }
        }
        _ => {}
    }
}
