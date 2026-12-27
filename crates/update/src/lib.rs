//! New versions of the app, and how they get onto everyone's computer.
//!
//! GitHub builds a release and signs it (`sign-release`). The Nerve server
//! fetches it and hands it out. The app checks the signature, tries whether
//! the new version starts on this computer, and takes its place.
//!
//! Neither the server nor the network has to be trusted: whatever wasn't
//! signed with the key that only GitHub has is refused.

mod install;
mod release;

pub use install::{Program, start_again, wait_for_previous};
pub use release::{PublicKey, Release, ReleaseFile, SecretKey, UPDATE_FILE, pack};
pub use semver::Version;

/// The version if GitHub built this as a release, which alone gets updates:
/// nobody wants the program they just compiled to be replaced.
pub const RELEASE: Option<&str> = match option_env!("NERVE_VERSION") {
    Some(version) if !version.is_empty() => Some(version),
    _ => None,
};

/// What this program calls itself.
pub const VERSION: &str = match RELEASE {
    Some(version) => version,
    None => env!("CARGO_PKG_VERSION"),
};

/// What releases call this kind of computer, if they are built for it.
pub const PLATFORM: Option<&str> = if cfg!(all(target_os = "windows", target_arch = "x86_64")) {
    Some("windows-x64")
} else if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
    Some("linux-x64")
} else if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
    Some("macos-arm64")
} else {
    None
};
