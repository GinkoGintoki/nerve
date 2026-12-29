fn main() {
    match std::env::var("CARGO_CFG_TARGET_OS").as_deref() {
        Ok("macos") => macos(),
        Ok("windows") => windows(),
        _ => {}
    }
}

/// The icon, and the manifest: what the app tells Windows about itself.
///
/// GPUI has a manifest of its own, which doesn't say that the app is made for
/// Windows 10 (see ours for what comes of that), and there can be only one.
/// It can't be turned off either: gpui-component asks for all of GPUI's
/// default features. But GPUI's is linked by name, as `gpui.lib`, and a
/// package's own folder is searched before those of its dependencies. So ours
/// has that name. CI looks into nerve.exe (`.github/check-icon.ps1`).
fn windows() {
    for file in ["icon.rc", "gpui.rc", "nerve.ico", "nerve.manifest"] {
        println!("cargo:rerun-if-changed=windows/{file}");
    }
    embed_resource::compile_for("windows/icon.rc", ["nerve"], embed_resource::NONE)
        .manifest_required()
        .expect("nerve.exe needs its icon");
    let only_make_it: [&str; 0] = [];
    embed_resource::compile_for("windows/gpui.rc", only_make_it, embed_resource::NONE)
        .manifest_required()
        .expect("nerve.exe needs its manifest");
    let folder = std::env::var("OUT_DIR").expect("cargo sets it");
    println!("cargo:rustc-link-search=native={folder}");
}

fn macos() {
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
